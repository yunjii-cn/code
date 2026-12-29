// 工具调用与流式事件类型（AW L2 自主执行层基础）
//
// 与 OpenAI Chat Completions function-calling 协议兼容，
// 供 Strata-T8 / MF / OpenAI 等端点共用。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// OpenAI 兼容的函数工具定义
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// 工具名（如 "file/read"）
    pub name: String,
    /// 工具用途说明（供模型决定是否调用）
    pub description: String,
    /// JSON Schema 参数描述
    #[serde(default)]
    pub parameters: Value,
}

impl ToolDefinition {
    /// 创建工具定义
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }

    /// 转为 OpenAI `tools` 数组中的单项
    pub fn to_openai_value(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            }
        })
    }
}

/// 模型发出的单次工具调用请求
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolCall {
    /// 调用 ID（回填 tool 消息时需原样带回）
    #[serde(default)]
    pub id: String,
    /// 工具名
    #[serde(default)]
    pub name: String,
    /// JSON 格式的参数字符串
    #[serde(default)]
    pub arguments: String,
}

/// 流式聊天事件（通过 mpsc 从引擎侧推送给 AgentLoop）
#[derive(Debug, Clone)]
pub enum LlmStreamEvent {
    /// 文本增量
    Delta(String),
    /// 本轮输出结束
    Done,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definition_to_openai_shape() {
        let def = ToolDefinition::new(
            "file/read",
            "读取文件",
            json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        );
        let v = def.to_openai_value();
        assert_eq!(v["type"], "function");
        assert_eq!(v["function"]["name"], "file/read");
        assert_eq!(v["function"]["parameters"]["properties"]["path"]["type"], "string");
    }
}
