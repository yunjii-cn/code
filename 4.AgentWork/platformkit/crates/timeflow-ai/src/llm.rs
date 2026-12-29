// LLM 引擎抽象 + 三种实现（OpenAI / Ollama / Mock）
// 设计文档: docs/TIMEFLOW-DESIGN.md § 4.4
//
// 隐身模式 → Ollama 本地模型（代码不上云）
// 同步/发布模式 → OpenAI 云端模型（更快更准）
// 测试 → Mock 引擎（不调用真实 API）

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::config::{AiConfig, LlmProvider, RoutingHint};
use crate::error::{AiError, Result};
use crate::tools::{LlmStreamEvent, ToolCall, ToolDefinition};
use serde_json::{json, Value};
use tokio::sync::mpsc;

/// LLM 消息（chat completion 格式）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LlmMessage {
    /// 角色：system / user / assistant / tool
    pub role: String,
    /// 内容
    #[serde(default)]
    pub content: String,
    /// tool 角色消息对应的调用 ID
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// assistant 消息携带的工具调用请求
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

impl LlmMessage {
    /// 创建 system 消息
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
            ..Default::default()
        }
    }

    /// 创建 user 消息
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
            ..Default::default()
        }
    }

    /// 创建 tool 回执消息
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            tool_call_id: Some(call_id.into()),
            ..Default::default()
        }
    }

    /// 创建 assistant 工具调用消息（OpenAI 标准结构）
    pub fn assistant_tool_calls(calls: Vec<ToolCall>, content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            tool_calls: Some(calls),
            ..Default::default()
        }
    }

    /// 转为 OpenAI Chat Completions 消息 JSON
    pub fn to_openai_value(&self) -> Value {
        let mut value = json!({
            "role": self.role,
            "content": self.content,
        });
        if let Some(id) = &self.tool_call_id {
            value["tool_call_id"] = json!(id);
        }
        if let Some(calls) = &self.tool_calls {
            value["tool_calls"] = json!(calls.iter().map(|c| json!({
                "id": c.id,
                "type": "function",
                "function": {
                    "name": c.name,
                    "arguments": c.arguments,
                }
            })).collect::<Vec<_>>());
        }
        value
    }
}

/// LLM 响应
#[derive(Debug, Clone, Default)]
pub struct LlmResponse {
    /// 生成的文本
    pub content: String,
    /// 使用的 token 数（可选）
    pub total_tokens: Option<u32>,
    /// 模型请求的工具调用（无工具调用时为空）
    pub tool_calls: Vec<ToolCall>,
}

/// LLM 引擎 trait
///
/// 所有 LLM 调用通过此 trait 抽象，便于切换提供方。
#[async_trait]
pub trait LlmEngine: Send + Sync {
    /// 引擎名称
    fn name(&self) -> &str;

    /// 聊天补全
    ///
    /// 参数：
    /// - `messages`: 消息列表（system + user）
    ///
    /// 返回生成的文本
    async fn chat(&self, messages: Vec<LlmMessage>) -> Result<LlmResponse>;

    /// 带工具定义的聊天补全；默认忽略工具，由支持 function-calling 的引擎覆写
    async fn chat_with_tools(
        &self,
        messages: Vec<LlmMessage>,
        _tools: Vec<ToolDefinition>,
    ) -> Result<LlmResponse> {
        self.chat(messages).await
    }

    /// 流式聊天补全（可带工具定义），增量文本通过 `tx` 推送
    async fn chat_stream_with_tools(
        &self,
        messages: Vec<LlmMessage>,
        tools: Vec<ToolDefinition>,
        tx: mpsc::Sender<LlmStreamEvent>,
    ) -> Result<LlmResponse> {
        let resp = self.chat_with_tools(messages, tools).await?;
        if !resp.content.is_empty() {
            let _ = tx.send(LlmStreamEvent::Delta(resp.content.clone())).await;
        }
        let _ = tx.send(LlmStreamEvent::Done).await;
        Ok(resp)
    }

    /// 简单单轮对话（便捷方法）
    async fn complete(&self, system: &str, user: &str) -> Result<String> {
        let messages = vec![
            LlmMessage::system(system),
            LlmMessage::user(user),
        ];
        let resp = self.chat(messages).await?;
        Ok(resp.content)
    }
}

// ===== OpenAI 引擎 =====

/// OpenAI Chat Completions 引擎
#[derive(Debug)]
pub struct OpenAiEngine {
    client: reqwest::Client,
    config: AiConfig,
}

impl OpenAiEngine {
    /// 创建 OpenAI 引擎
    pub fn new(config: AiConfig) -> Result<Self> {
        Self::with_routing_hint(config, None)
    }

    /// 创建带路由提示的引擎（MF 模式用）
    ///
    /// `hint` 非 None 时，会在请求头注入 `X-Model-Preference: {hint}`，
    /// MF 据此做智能路由（Code→DeepSeek-Coder, Reasoning→Claude, 等）
    pub fn with_routing_hint(config: AiConfig, hint: Option<RoutingHint>) -> Result<Self> {
        let api_key = config
            .api_key
            .as_ref()
            .ok_or(AiError::MissingApiKey)?;

        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .default_headers({
                let mut headers = reqwest::header::HeaderMap::new();
                headers.insert(
                    reqwest::header::AUTHORIZATION,
                    reqwest::header::HeaderValue::from_str(&format!("Bearer {}", api_key))
                        .map_err(|e| AiError::Config(format!("无效 API key: {}", e)))?,
                );
                // MF 智能路由提示
                if let Some(h) = hint {
                    headers.insert(
                        reqwest::header::HeaderName::from_static("x-model-preference"),
                        reqwest::header::HeaderValue::from_static(h.as_str()),
                    );
                }
                headers
            })
            .build()?;

        Ok(Self { client, config })
    }

    fn openai_url(&self) -> String {
        format!("{}/chat/completions", self.config.base_url.trim_end_matches('/'))
    }

    fn build_body(&self, messages: &[LlmMessage], tools: &[ToolDefinition], stream: bool) -> Value {
        let mut body = json!({
            "model": self.config.model,
            "messages": messages.iter().map(|m| m.to_openai_value()).collect::<Vec<_>>(),
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
            "stream": stream,
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools.iter().map(|t| t.to_openai_value()).collect::<Vec<_>>());
        }
        body
    }

    fn parse_response(value: &Value) -> Result<LlmResponse> {
        let message = value
            .pointer("/choices/0/message")
            .ok_or_else(|| AiError::InvalidResponse(format!("无法解析响应: {}", value)))?;
        let content = message
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        let tool_calls = message
            .get("tool_calls")
            .and_then(|t| t.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|tc| ToolCall {
                        id: tc.get("id").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                        name: tc.pointer("/function/name").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                        arguments: tc.pointer("/function/arguments").and_then(|s| s.as_str()).unwrap_or("{}").to_string(),
                    })
                    .filter(|tc| !tc.name.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let total_tokens = value
            .get("usage")
            .and_then(|u| u.get("total_tokens"))
            .and_then(|t| t.as_u64())
            .map(|t| t as u32);
        Ok(LlmResponse {
            content,
            total_tokens,
            tool_calls,
        })
    }

    async fn send_plain(&self, body: Value) -> Result<LlmResponse> {
        let resp = self.client.post(self.openai_url()).json(&body).send().await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(AiError::InvalidResponse(format!(
                "OpenAI API 返回 {}: {}",
                status, text
            )));
        }
        let value: Value = serde_json::from_str(&text)?;
        Self::parse_response(&value)
    }
}

#[async_trait]
impl LlmEngine for OpenAiEngine {
    fn name(&self) -> &str {
        "openai"
    }

    async fn chat(&self, messages: Vec<LlmMessage>) -> Result<LlmResponse> {
        let body = self.build_body(&messages, &[], false);
        self.send_plain(body).await
    }

    async fn chat_with_tools(
        &self,
        messages: Vec<LlmMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<LlmResponse> {
        let body = self.build_body(&messages, &tools, false);
        self.send_plain(body).await
    }

    async fn chat_stream_with_tools(
        &self,
        messages: Vec<LlmMessage>,
        tools: Vec<ToolDefinition>,
        tx: mpsc::Sender<LlmStreamEvent>,
    ) -> Result<LlmResponse> {
        let body = self.build_body(&messages, &tools, true);
        let mut resp = self.client.post(self.openai_url()).json(&body).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await?;
            return Err(AiError::InvalidResponse(format!(
                "OpenAI API 返回 {}: {}",
                status, text
            )));
        }

        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.contains("event-stream"))
            .unwrap_or(false);
        if !is_sse {
            let text = resp.text().await?;
            let value: Value = serde_json::from_str(&text)?;
            let result = Self::parse_response(&value)?;
            if !result.content.is_empty() {
                let _ = tx.send(LlmStreamEvent::Delta(result.content.clone())).await;
            }
            let _ = tx.send(LlmStreamEvent::Done).await;
            return Ok(result);
        }

        let mut buffer = String::new();
        let mut content = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut total_tokens = None;
        let mut done = false;

        'outer: while let Some(chunk) = resp.chunk().await? {
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buffer.find('\n') {
                let line = buffer[..pos].trim_end_matches('\r').to_string();
                buffer.drain(..pos + 1);
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    done = true;
                    break;
                }
                let Ok(value) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(tokens) = value
                    .get("usage")
                    .and_then(|u| u.get("total_tokens"))
                    .and_then(|t| t.as_u64())
                {
                    total_tokens = Some(tokens as u32);
                }
                let Some(delta) = value.pointer("/choices/0/delta") else {
                    continue;
                };
                if let Some(piece) = delta.get("content").and_then(|c| c.as_str()) {
                    if !piece.is_empty() {
                        content.push_str(piece);
                        let _ = tx.send(LlmStreamEvent::Delta(piece.to_string())).await;
                    }
                }
                if let Some(calls) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                    for call in calls {
                        let index = call.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                        while tool_calls.len() <= index {
                            tool_calls.push(ToolCall::default());
                        }
                        if let Some(id) = call.get("id").and_then(|s| s.as_str()) {
                            if !id.is_empty() {
                                tool_calls[index].id = id.to_string();
                            }
                        }
                        if let Some(name) = call.pointer("/function/name").and_then(|s| s.as_str()) {
                            if !name.is_empty() {
                                tool_calls[index].name.push_str(name);
                            }
                        }
                        if let Some(args) = call.pointer("/function/arguments").and_then(|s| s.as_str()) {
                            tool_calls[index].arguments.push_str(args);
                        }
                    }
                }
            }
            if done {
                break 'outer;
            }
        }

        tool_calls.retain(|tc| !tc.name.is_empty());
        let _ = tx.send(LlmStreamEvent::Done).await;
        Ok(LlmResponse {
            content,
            total_tokens,
            tool_calls,
        })
    }
}

// ===== Ollama 引擎 =====

/// Ollama 本地模型引擎
#[derive(Debug)]
pub struct OllamaEngine {
    client: reqwest::Client,
    config: AiConfig,
}

impl OllamaEngine {
    /// 创建 Ollama 引擎
    pub fn new(config: AiConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()?;
        Ok(Self { client, config })
    }
}

#[async_trait]
impl LlmEngine for OllamaEngine {
    fn name(&self) -> &str {
        "ollama"
    }

    async fn chat(&self, messages: Vec<LlmMessage>) -> Result<LlmResponse> {
        let url = format!("{}/api/chat", self.config.base_url.trim_end_matches('/'));

        let body = serde_json::json!({
            "model": self.config.model,
            "messages": messages,
            "stream": false,
            "options": {
                "temperature": self.config.temperature,
                "num_predict": self.config.max_tokens,
            }
        });

        let resp = self.client.post(&url).json(&body).send().await?;
        let status = resp.status();
        let text = resp.text().await?;

        if !status.is_success() {
            return Err(AiError::InvalidResponse(format!(
                "Ollama API 返回 {}: {}",
                status, text
            )));
        }

        let value: serde_json::Value = serde_json::from_str(&text)?;
        let content = value
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .ok_or_else(|| AiError::InvalidResponse(format!("无法解析响应: {}", text)))?
            .to_string();

        let total_tokens = value
            .get("eval_count")
            .and_then(|t| t.as_u64())
            .map(|t| t as u32);

        Ok(LlmResponse {
            content,
            total_tokens,
            tool_calls: Vec::new(),
        })
    }
}

// ===== Mock 引擎（测试用）=====

/// Mock 引擎：返回预设的固定响应
pub struct MockEngine {
    /// 预设响应
    pub response: String,
}

impl MockEngine {
    /// 创建 Mock 引擎，返回指定内容
    pub fn new(response: impl Into<String>) -> Self {
        Self {
            response: response.into(),
        }
    }

    /// 创建返回 Conventional Commits 格式的 Mock
    pub fn conventional_commit() -> Self {
        Self::new("feat: 添加用户登录功能".to_string())
    }
}

impl Default for MockEngine {
    fn default() -> Self {
        Self::new("mock response")
    }
}

#[async_trait]
impl LlmEngine for MockEngine {
    fn name(&self) -> &str {
        "mock"
    }

    async fn chat(&self, _messages: Vec<LlmMessage>) -> Result<LlmResponse> {
        Ok(LlmResponse {
            content: self.response.clone(),
            total_tokens: Some(42),
            tool_calls: Vec::new(),
        })
    }
}

// ===== 工厂函数 =====

/// 根据配置创建对应的 LLM 引擎
pub fn create_engine(config: AiConfig) -> Result<Box<dyn LlmEngine>> {
    match config.provider {
        LlmProvider::OpenAi => Ok(Box::new(OpenAiEngine::new(config)?)),
        LlmProvider::Mf => {
            let hint = config.routing_hint;
            Ok(Box::new(OpenAiEngine::with_routing_hint(config, Some(hint))?))
        }
        LlmProvider::Ollama => Ok(Box::new(OllamaEngine::new(config)?)),
        LlmProvider::Mock => Ok(Box::new(MockEngine::conventional_commit())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mock_engine_chat() {
        let engine = MockEngine::new("hello world");
        let messages = vec![
            LlmMessage::system("you are a helper"),
            LlmMessage::user("hi"),
        ];
        let resp = engine.chat(messages).await.unwrap();
        assert_eq!(resp.content, "hello world");
        assert_eq!(resp.total_tokens, Some(42));
    }

    #[tokio::test]
    async fn test_mock_engine_complete() {
        let engine = MockEngine::new("test response");
        let result = engine.complete("system", "user").await.unwrap();
        assert_eq!(result, "test response");
    }

    #[tokio::test]
    async fn test_mock_engine_conventional_commit() {
        let engine = MockEngine::conventional_commit();
        let result = engine.complete("s", "u").await.unwrap();
        assert!(result.starts_with("feat:"));
    }

    #[test]
    fn test_create_engine_mock() {
        let config = AiConfig::mock();
        let engine = create_engine(config).unwrap();
        assert_eq!(engine.name(), "mock");
    }

    #[test]
    fn test_create_engine_ollama() {
        let config = AiConfig::ollama();
        let engine = create_engine(config).unwrap();
        assert_eq!(engine.name(), "ollama");
    }

    #[test]
    fn test_openai_engine_requires_api_key() {
        let mut config = AiConfig::openai("sk-test");
        config.api_key = None;
        let result = OpenAiEngine::new(config);
        assert!(result.is_err());
        match result.unwrap_err() {
            AiError::MissingApiKey => {}
            _ => panic!("期望 MissingApiKey 错误"),
        }
    }

    #[test]
    fn test_llm_message_helpers() {
        let sys = LlmMessage::system("you are a bot");
        assert_eq!(sys.role, "system");
        assert_eq!(sys.content, "you are a bot");

        let user = LlmMessage::user("hello");
        assert_eq!(user.role, "user");
        assert_eq!(user.content, "hello");
    }
}
