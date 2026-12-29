// CLI 执行器适配层（AW 内部执行后端）
//
// 把 Claude Code / OpenCode / Codex 封装为 AW 执行任务时选用的内部后端，
// 统一输入（任务 + cwd + 本地模型端点）与输出（文本 + 退出码 + 耗时）。
//
// 语义边界：这不是「AW 把任务派给另一个 AI 协调者」，而是 AW 自己执行时
// 选择的具体工具；协调、判停、验收与 L0/事件写权威仍归 TK/PM。

use crate::error::{Result, TeamError};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command;

/// 内部执行后端类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutorKind {
    /// Claude Code（本地 Qwen4 32K 首选，需 SIMPLE=1）
    ClaudeCode,
    /// OpenCode（TK 生态默认执行引擎）
    OpenCode,
    /// Codex CLI（Responses 协议）
    Codex,
}

impl ExecutorKind {
    /// 按名称解析（大小写不敏感）
    pub fn parse_lossy(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claudecode" => Some(Self::ClaudeCode),
            "opencode" | "open-code" => Some(Self::OpenCode),
            "codex" | "codex-cli" => Some(Self::Codex),
            _ => None,
        }
    }

    /// 展示名
    pub fn label(&self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::OpenCode => "OpenCode",
            Self::Codex => "Codex",
        }
    }
}

/// 执行器调用请求
#[derive(Debug, Clone)]
pub struct ExecutorRequest {
    /// 内部执行后端
    pub kind: ExecutorKind,
    /// 任务提示词
    pub prompt: String,
    /// 工作目录
    pub cwd: PathBuf,
    /// 本地 OpenAI 兼容端点（如 http://127.0.0.1:18080/v1）
    pub base_url: String,
    /// 模型名
    pub model: String,
    /// 上下文窗口 token 数
    pub context_tokens: u32,
    /// 超时秒数（默认 600）
    pub timeout_secs: u64,
    /// 附加/覆盖环境变量
    pub extra_env: HashMap<String, String>,
}

impl ExecutorRequest {
    /// 创建请求（使用默认超时与空附加环境）
    pub fn new(kind: ExecutorKind, prompt: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            kind,
            prompt: prompt.into(),
            cwd: cwd.into(),
            base_url: "http://127.0.0.1:18080/v1".to_string(),
            model: "qwen4-35b-a3b-ud-q4_k_xl".to_string(),
            context_tokens: 32768,
            timeout_secs: 600,
            extra_env: HashMap::new(),
        }
    }
}

/// 执行器调用结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutorResult {
    /// 执行后端名
    pub kind: String,
    /// 标准输出（为空时取标准错误）
    pub output: String,
    /// 退出码（超时为 None）
    pub exit_code: Option<i32>,
    /// 耗时（毫秒）
    pub elapsed_ms: u64,
    /// 实际执行的命令（不含环境变量明文）
    pub command: String,
}

/// 执行器适配层（只暴露白名单命令，不经 shell）
pub struct ExecutorAdapter;

impl ExecutorAdapter {
    /// 计算命令、参数与环境变量（纯函数，便于单测与审计）
    pub fn build_command(
        req: &ExecutorRequest,
    ) -> Result<(String, Vec<String>, HashMap<String, String>)> {
        let mut env = HashMap::new();
        let base_no_v1 = req.base_url.trim_end_matches('/').trim_end_matches("/v1");
        let (program, args) = match req.kind {
            ExecutorKind::ClaudeCode => {
                for key in [
                    "ANTHROPIC_MODEL",
                    "ANTHROPIC_SMALL_FAST_MODEL",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL",
                    "ANTHROPIC_DEFAULT_OPUS_MODEL",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                ] {
                    env.insert(key.to_string(), req.model.clone());
                }
                env.insert("ANTHROPIC_BASE_URL".to_string(), base_no_v1.to_string());
                env.insert("ANTHROPIC_AUTH_TOKEN".to_string(), "local-strata".to_string());
                env.insert("CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_string(), req.context_tokens.to_string());
                env.insert("CLAUDE_CODE_MAX_OUTPUT_TOKENS".to_string(), "4096".to_string());
                env.insert("CLAUDE_CODE_SIMPLE".to_string(), "1".to_string());
                env.insert("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_string(), "1".to_string());
                env.insert("DISABLE_AUTOUPDATER".to_string(), "1".to_string());
                env.insert("DISABLE_TELEMETRY".to_string(), "1".to_string());
                (
                    "claude".to_string(),
                    vec![
                        "-p".to_string(),
                        req.prompt.clone(),
                        "--dangerously-skip-permissions".to_string(),
                        "--output-format".to_string(),
                        "json".to_string(),
                    ],
                )
            }
            ExecutorKind::OpenCode => {
                (
                    "npm".to_string(),
                    vec![
                        "exec".to_string(),
                        "--yes".to_string(),
                        "--package=opencode-ai@1.19.6".to_string(),
                        "--".to_string(),
                        "opencode".to_string(),
                        "run".to_string(),
                        "--format".to_string(),
                        "json".to_string(),
                        req.prompt.clone(),
                    ],
                )
            }
            ExecutorKind::Codex => {
                env.insert("STRATA_API_KEY".to_string(), "local-strata".to_string());
                (
                    "codex".to_string(),
                    vec![
                        "exec".to_string(),
                        "--ignore-user-config".to_string(),
                        "--skip-git-repo-check".to_string(),
                        "--dangerously-bypass-approvals-and-sandbox".to_string(),
                        "-c".to_string(),
                        format!("model=\"{}\"", req.model),
                        "-c".to_string(),
                        "model_provider=\"strata\"".to_string(),
                        "-c".to_string(),
                        "model_providers.strata.name=\"Strata (local)\"".to_string(),
                        "-c".to_string(),
                        format!("model_providers.strata.base_url=\"{}\"", req.base_url),
                        "-c".to_string(),
                        "model_providers.strata.wire_api=\"responses\"".to_string(),
                        "-c".to_string(),
                        "model_providers.strata.env_key=\"STRATA_API_KEY\"".to_string(),
                        "-c".to_string(),
                        format!("model_context_window={}", req.context_tokens),
                        "-c".to_string(),
                        "model_auto_compact_token_limit=15000".to_string(),
                        req.prompt.clone(),
                    ],
                )
            }
        };
        env.extend(req.extra_env.clone());
        Ok((program, args, env))
    }

    /// 执行任务（无 shell，带超时与工作目录约束）
    pub async fn run(req: ExecutorRequest) -> Result<ExecutorResult> {
        if !req.cwd.is_dir() {
            return Err(TeamError::Config(format!(
                "工作目录不存在: {}",
                req.cwd.display()
            )));
        }
        let (program, args, env) = Self::build_command(&req)?;
        let command = format!("{} {}", program, args.join(" "));
        let started = Instant::now();

        let (launch_program, launch_args) = resolve_launcher(&program, &args);
        let child = Command::new(&launch_program)
            .args(&launch_args)
            .envs(&env)
            .current_dir(&req.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                TeamError::Other(format!("无法启动执行器 {}（请确认已安装）: {e}", program))
            })?;

        // 超时丢弃 Future 时 kill_on_drop 会终止子进程
        let output = match tokio::time::timeout(
            Duration::from_secs(req.timeout_secs),
            child.wait_with_output(),
        )
        .await
        {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(TeamError::Other(format!("执行器等待失败: {e}"))),
            Err(_) => {
                return Err(TeamError::Other(format!(
                    "执行器 {} 超时（{}s）",
                    program, req.timeout_secs
                )));
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        Ok(ExecutorResult {
            kind: req.kind.label().to_string(),
            output: if stdout.trim().is_empty() { stderr } else { stdout },
            exit_code: output.status.code(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            command,
        })
    }
}

/// Windows 下把 .cmd/.bat 解析为可直接 CreateProcess 的 exe 或 node 脚本；
/// 其他平台原样返回。回退到 `cmd.exe /D /S /C`。
fn resolve_launcher(program: &str, args: &[String]) -> (String, Vec<String>) {
    if !cfg!(windows) {
        return (program.to_string(), args.to_vec());
    }
    let Some(found) = find_executable(program) else {
        return (program.to_string(), args.to_vec());
    };
    let ext = found
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext != "cmd" && ext != "bat" {
        return (found.to_string_lossy().to_string(), args.to_vec());
    }
    if let Some(parent) = found.parent() {
        let dp0 = format!("{}\\", parent.display());
        if let Ok(content) = std::fs::read_to_string(&found) {
            for line in content.lines().rev() {
                for token in line.split('"') {
                    let candidate = token
                        .replace("%~dp0", &dp0)
                        .replace("%dp0%", &dp0)
                        .trim()
                        .to_string();
                    let is_js = candidate.to_ascii_lowercase().ends_with(".js");
                    let is_exe = candidate.to_ascii_lowercase().ends_with(".exe");
                    if (is_js || is_exe) && Path::new(&candidate).is_file() {
                        if is_js {
                            if let Some(node) = find_executable("node") {
                                let mut final_args = vec![candidate];
                                final_args.extend_from_slice(args);
                                return (node.to_string_lossy().to_string(), final_args);
                            }
                        } else {
                            return (candidate, args.to_vec());
                        }
                    }
                }
            }
        }
    }
    let mut cmdline = format!("\"{}\"", found.display());
    for arg in args {
        cmdline.push_str(&format!(" \"{}\"", arg.replace('"', "\\\"")));
    }
    (
        "cmd.exe".to_string(),
        vec!["/D".to_string(), "/S".to_string(), "/C".to_string(), cmdline],
    )
}

/// 检查执行器命令是否可在 PATH 中找到（Windows 使用 where，其余使用 which）
pub fn find_executable(program: &str) -> Option<PathBuf> {
    let finder = if cfg!(windows) { "where" } else { "which" };
    let output = std::process::Command::new(finder)
        .arg(program)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let rank = |ext: &str| match ext {
        "exe" => 3,
        "cmd" | "bat" => 2,
        "" => 1,
        _ => 0,
    };
    let mut best: Option<(u8, PathBuf)> = None;
    for line in text.lines() {
        let candidate = PathBuf::from(line.trim());
        if candidate.as_os_str().is_empty() {
            continue;
        }
        let ext = candidate
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let score = rank(&ext);
        if best.as_ref().map(|(prev, _)| score > *prev).unwrap_or(true) {
            best = Some((score, candidate));
        }
    }
    best.map(|(_, path)| path)
}

/// 校验路径在允许根目录内（词法归一化，防 .. 越界）
pub fn ensure_within_root(root: &Path, candidate: &Path) -> Result<PathBuf> {
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let normalize = |p: &Path| -> PathBuf {
        use std::path::Component;
        let mut out: Vec<Component<'_>> = Vec::new();
        for comp in p.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if matches!(out.last(), Some(Component::Normal(_))) {
                        out.pop();
                    }
                }
                other => out.push(other),
            }
        }
        out.iter().collect()
    };
    let normalized_root = normalize(root);
    let normalized = normalize(&resolved);
    if !normalized.starts_with(&normalized_root) {
        return Err(TeamError::Config(format!(
            "路径越界：{} 不在 {} 内",
            candidate.display(),
            root.display()
        )));
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_executor_kind() {
        assert_eq!(ExecutorKind::parse_lossy("claude"), Some(ExecutorKind::ClaudeCode));
        assert_eq!(ExecutorKind::parse_lossy("OpenCode"), Some(ExecutorKind::OpenCode));
        assert_eq!(ExecutorKind::parse_lossy("codex-cli"), Some(ExecutorKind::Codex));
        assert_eq!(ExecutorKind::parse_lossy("unknown"), None);
    }

    #[test]
    fn claude_command_uses_simple_and_strips_v1() {
        let req = ExecutorRequest::new(ExecutorKind::ClaudeCode, "修复 bug", PathBuf::from("."));
        let (program, args, env) = ExecutorAdapter::build_command(&req).unwrap();
        assert_eq!(program, "claude");
        assert!(args.contains(&"--dangerously-skip-permissions".to_string()));
        assert_eq!(env.get("ANTHROPIC_BASE_URL").unwrap(), "http://127.0.0.1:18080");
        assert_eq!(env.get("CLAUDE_CODE_SIMPLE").unwrap(), "1");
        assert_eq!(env.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS").unwrap(), "32768");
        assert_eq!(env.get("ANTHROPIC_MODEL").unwrap(), "qwen4-35b-a3b-ud-q4_k_xl");
    }

    #[test]
    fn codex_command_uses_strata_provider() {
        let req = ExecutorRequest::new(ExecutorKind::Codex, "修复 bug", PathBuf::from("."));
        let (program, args, env) = ExecutorAdapter::build_command(&req).unwrap();
        assert_eq!(program, "codex");
        assert!(args.contains(&"model_provider=\"strata\"".to_string()));
        assert_eq!(env.get("STRATA_API_KEY").unwrap(), "local-strata");
    }

    #[test]
    fn opencode_command_pins_version() {
        let req = ExecutorRequest::new(ExecutorKind::OpenCode, "修复 bug", PathBuf::from("."));
        let (program, args, _) = ExecutorAdapter::build_command(&req).unwrap();
        assert_eq!(program, "npm");
        assert!(args.contains(&"--package=opencode-ai@1.19.6".to_string()));
    }

    #[test]
    fn ensure_within_root_rejects_escape() {
        let root = Path::new("E:/work/aw");
        assert!(ensure_within_root(root, Path::new("src/main.rs")).is_ok());
        assert!(ensure_within_root(root, Path::new("../secret.txt")).is_err());
    }
}
