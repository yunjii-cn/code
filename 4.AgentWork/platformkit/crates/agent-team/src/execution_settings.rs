// 执行层用户设置（预算 / 超时）
//
// 把 P10 引入的 max_history_chars / tool_timeout_secs / approval_timeout_secs
// 与 ACP session/load 历史预算收敛为一份持久化配置：
//   <root>/.aw/execution-settings.json
// 优先级：内置默认 < 环境变量 < 用户设置文件；0 表示关闭裁剪 / 不限制超时。

use crate::agent_loop::AgentLoopConfig;
use crate::context_budget::DEFAULT_MAX_HISTORY_CHARS;
use crate::error::{Result, TeamError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const SETTINGS_FILE: &str = "execution-settings.json";
pub const DEFAULT_ACP_HISTORY_CHARS: usize = 12000;
const MAX_HISTORY_CHARS_LIMIT: usize = 2_000_000;
const MAX_TIMEOUT_SECS_LIMIT: u64 = 86_400;

/// 执行层可配置参数（均为 0 = 关闭限制）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionSettings {
    /// AgentLoop 每轮调用的上下文字符预算
    pub max_history_chars: usize,
    /// ACP session/load 返回给客户端的历史字符预算
    pub acp_history_chars: usize,
    /// 单次工具执行超时（秒）
    pub tool_timeout_secs: u64,
    /// 工具审批等待超时（秒，超时自动拒绝）
    pub approval_timeout_secs: u64,
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

impl Default for ExecutionSettings {
    fn default() -> Self {
        Self {
            max_history_chars: env_usize("AW_MAX_HISTORY_CHARS", DEFAULT_MAX_HISTORY_CHARS),
            acp_history_chars: env_usize("AW_ACP_HISTORY_CHARS", DEFAULT_ACP_HISTORY_CHARS),
            tool_timeout_secs: env_u64("AW_TOOL_TIMEOUT_SECS", 60),
            approval_timeout_secs: env_u64("AW_APPROVAL_TIMEOUT_SECS", 300),
        }
    }
}

impl ExecutionSettings {
    /// 设置文件路径：<root>/.aw/execution-settings.json
    pub fn path(root: impl AsRef<Path>) -> PathBuf {
        root.as_ref().join(".aw").join(SETTINGS_FILE)
    }

    /// 读取设置；文件不存在时返回默认值，文件损坏时返回错误
    pub fn load(root: impl AsRef<Path>) -> Result<Self> {
        let path = Self::path(root);
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| TeamError::Other(format!("读取执行设置失败: {e}")))?;
        let raw: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| TeamError::Other(format!("执行设置 JSON 解析失败: {e}")))?;
        let defaults = Self::default();
        // 允许部分字段，缺省项沿用默认/环境变量值
        let get_usize = |key: &str, fallback: usize| -> Result<usize> {
            match raw.get(key) {
                None | Some(serde_json::Value::Null) => Ok(fallback),
                Some(v) => v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| TeamError::Other(format!("执行设置 {key} 必须为非负整数"))),
            }
        };
        let get_u64 = |key: &str, fallback: u64| -> Result<u64> {
            match raw.get(key) {
                None | Some(serde_json::Value::Null) => Ok(fallback),
                Some(v) => v
                    .as_u64()
                    .ok_or_else(|| TeamError::Other(format!("执行设置 {key} 必须为非负整数"))),
            }
        };
        let settings = Self {
            max_history_chars: get_usize("max_history_chars", defaults.max_history_chars)?,
            acp_history_chars: get_usize("acp_history_chars", defaults.acp_history_chars)?,
            tool_timeout_secs: get_u64("tool_timeout_secs", defaults.tool_timeout_secs)?,
            approval_timeout_secs: get_u64("approval_timeout_secs", defaults.approval_timeout_secs)?,
        };
        settings.validate()?;
        Ok(settings)
    }

    /// 读取设置；文件损坏时降级为默认值（不阻断主流程）
    pub fn load_or_default(root: impl AsRef<Path>) -> Self {
        Self::load(root).unwrap_or_default()
    }

    /// 原子写入设置
    pub fn save(&self, root: impl AsRef<Path>) -> Result<()> {
        self.validate()?;
        let path = Self::path(root);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| TeamError::Other(format!("创建执行设置目录失败: {e}")))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| TeamError::Other(format!("序列化执行设置失败: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)
            .map_err(|e| TeamError::Other(format!("写入临时执行设置失败: {e}")))?;
        std::fs::rename(&tmp, &path)
            .map_err(|e| TeamError::Other(format!("替换执行设置失败: {e}")))?;
        Ok(())
    }

    /// 校验范围，防止极端输入撑爆磁盘/内存或让会话永远等待
    pub fn validate(&self) -> Result<()> {
        if self.max_history_chars > MAX_HISTORY_CHARS_LIMIT {
            return Err(TeamError::Other(format!(
                "max_history_chars 不能超过 {MAX_HISTORY_CHARS_LIMIT}"
            )));
        }
        if self.acp_history_chars > MAX_HISTORY_CHARS_LIMIT {
            return Err(TeamError::Other(format!(
                "acp_history_chars 不能超过 {MAX_HISTORY_CHARS_LIMIT}"
            )));
        }
        if self.tool_timeout_secs > MAX_TIMEOUT_SECS_LIMIT {
            return Err(TeamError::Other(format!(
                "tool_timeout_secs 不能超过 {MAX_TIMEOUT_SECS_LIMIT}"
            )));
        }
        if self.approval_timeout_secs > MAX_TIMEOUT_SECS_LIMIT {
            return Err(TeamError::Other(format!(
                "approval_timeout_secs 不能超过 {MAX_TIMEOUT_SECS_LIMIT}"
            )));
        }
        Ok(())
    }

    /// 应用到 AgentLoopConfig（只覆盖预算与超时三项，不动身份/会话字段）
    pub fn apply_to(&self, config: &mut AgentLoopConfig) {
        config.max_history_chars = self.max_history_chars;
        config.tool_timeout_secs = self.tool_timeout_secs;
        config.approval_timeout_secs = self.approval_timeout_secs;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_and_partial_override() {
        let root = std::env::temp_dir().join(format!(
            "aw_exec_settings_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let custom = ExecutionSettings {
            max_history_chars: 16000,
            acp_history_chars: 9000,
            tool_timeout_secs: 30,
            approval_timeout_secs: 120,
        };
        custom.save(&root).unwrap();
        assert_eq!(ExecutionSettings::load(&root).unwrap(), custom);
        assert_eq!(ExecutionSettings::load_or_default(&root), custom);

        // 部分字段文件：其余沿用默认
        std::fs::write(ExecutionSettings::path(&root), r#"{"tool_timeout_secs": 15}"#).unwrap();
        let partial = ExecutionSettings::load(&root).unwrap();
        assert_eq!(partial.tool_timeout_secs, 15);
        assert_eq!(partial.max_history_chars, ExecutionSettings::default().max_history_chars);

        // 损坏文件
        std::fs::write(ExecutionSettings::path(&root), "{not-json").unwrap();
        assert!(ExecutionSettings::load(&root).is_err());
        assert_eq!(ExecutionSettings::load_or_default(&root), ExecutionSettings::default());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn validate_rejects_extreme_values() {
        let bad = ExecutionSettings {
            max_history_chars: MAX_HISTORY_CHARS_LIMIT + 1,
            ..Default::default()
        };
        assert!(bad.save(std::env::temp_dir()).is_err());
        let bad = ExecutionSettings {
            tool_timeout_secs: MAX_TIMEOUT_SECS_LIMIT + 1,
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn apply_to_updates_only_budget_and_timeouts() {
        let settings = ExecutionSettings {
            max_history_chars: 8000,
            acp_history_chars: 4000,
            tool_timeout_secs: 12,
            approval_timeout_secs: 45,
        };
        let mut config = AgentLoopConfig::default();
        config.max_rounds = 3;
        settings.apply_to(&mut config);
        assert_eq!(config.max_history_chars, 8000);
        assert_eq!(config.tool_timeout_secs, 12);
        assert_eq!(config.approval_timeout_secs, 45);
        assert_eq!(config.max_rounds, 3);
    }
}
